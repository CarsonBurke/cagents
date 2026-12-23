package dev.cagents.mobile.android.push

import android.app.KeyguardManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.lifecycle.compose.LifecycleResumeEffect
import androidx.lifecycle.compose.LifecycleStartEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.android.OpenConversationActivity
import dev.cagents.mobile.android.graph
import dev.cagents.mobile.android.lock.Gate
import dev.cagents.mobile.android.lock.PromptOutcome
import dev.cagents.mobile.android.lock.rememberUnlockPrompt
import dev.cagents.mobile.android.lock.unlockRequest
import dev.cagents.mobile.android.ui.CagentsTheme
import dev.cagents.mobile.android.ui.ReviewRequest
import dev.cagents.mobile.client.NotifiedAnswer
import kotlin.time.Duration.Companion.milliseconds
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull

/**
 * What a notification's buttons do: give an answer, or show the whole
 * request with its answers where the notification can't.
 *
 * Every way in is the app's own: neither [AnswerReceiver] nor
 * [AnswerActivity] is exported, and what they get is immutable. A locked
 * phone is unlocked first, by Android, which asks before an action that
 * needs it (from Android 12) or that starts an activity runs. The app lock
 * asks as it does on opening the app, over whatever the person is doing, so
 * they needn't leave it to answer.
 */
object NotificationAnswers {
    /** Gives [answer]. With the app lock [locks], it may have to ask for the person first. */
    fun give(context: Context, answer: NotifiedAnswer, locks: Boolean): PendingIntent {
        // Before Android 12 only starting an activity makes a locked phone ask to be unlocked.
        val asks = locks || Build.VERSION.SDK_INT < Build.VERSION_CODES.S
        val target = if (asks) AnswerActivity::class.java else AnswerReceiver::class.java
        val intent = Intent(context, target).setData(address(answer, answer.answer.label)).putExtra(ANSWER, answer.encode())
        return if (asks) PendingIntent.getActivity(context, 0, intent, FLAGS) else PendingIntent.getBroadcast(context, 0, intent, FLAGS)
    }

    /** Shows the whole request that [any] of its answers names, to answer it there. */
    fun review(context: Context, any: NotifiedAnswer): PendingIntent = PendingIntent.getActivity(
        context,
        0,
        Intent(context, AnswerActivity::class.java).setData(address(any, "")).putExtra(REVIEWED, any.encode()),
        FLAGS,
    )

    /** Tells each button's PendingIntent apart, as extras don't. */
    private fun address(answer: NotifiedAnswer, does: String): Uri = Uri.Builder().scheme("cagents-answer").authority(answer.computer)
        .appendPath(answer.session).appendPath(answer.token).appendPath(does).build()

    /** The answer [intent] gives. */
    fun given(intent: Intent): NotifiedAnswer? = intent.getStringExtra(ANSWER)?.let(NotifiedAnswer::decode)

    /** One of the answers to the request [intent] shows. */
    fun reviewed(intent: Intent): NotifiedAnswer? = intent.getStringExtra(REVIEWED)?.let(NotifiedAnswer::decode)

    /** Gives [answer], which the person has just tapped, unless its request has been answered or replaced since it was drawn. */
    fun give(context: Context, answer: NotifiedAnswer): AgentNotifications.Tapped {
        val given = answer.copy(givenAt = System.currentTimeMillis())
        return context.graph.agentNotifications.tapped(given).also {
            if (it == AgentNotifications.Tapped.Taken) AnswerWorker.enqueue(context, given)
        }
    }

    /**
     * Whether the phone is unlocked. Android unlocks it before it does what
     * a notification's button asks from the lock screen, but says so only a
     * moment after; a watch or another app that reads notifications can ask
     * it of a locked phone too.
     */
    suspend fun unlocked(context: Context): Boolean {
        val keyguard = context.getSystemService(KeyguardManager::class.java) ?: return true
        return withTimeoutOrNull(UNLOCKING) {
            while (keyguard.isDeviceLocked) delay(UNLOCKING_LOOK)
            true
        } == true
    }

    const val STILL_LOCKED = "Nothing was answered: unlock this phone first."

    private val UNLOCKING = 3.seconds
    private val UNLOCKING_LOOK = 50.milliseconds

    private const val FLAGS = PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
    private const val ANSWER = "dev.cagents.mobile.extra.ANSWER"
    private const val REVIEWED = "dev.cagents.mobile.extra.REVIEWED"
}

/** Gives a notification's answer without leaving the shade, where the app lock is off. */
class AnswerReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val answer = NotificationAnswers.given(intent) ?: return
        val app = context.applicationContext
        val pending = goAsync()
        app.graph.scope.launch(Dispatchers.Main) {
            try {
                when {
                    !NotificationAnswers.unlocked(app) -> app.graph.agentNotifications.notTaken(answer, NotificationAnswers.STILL_LOCKED)
                    // Turned on since this was drawn; it is about to be drawn again.
                    app.graph.lock.enabled.value -> app.graph.agentNotifications.notTaken(answer, "Nothing was answered. Try again.")
                    else -> NotificationAnswers.give(app, answer)
                }
            } finally {
                pending.finish()
            }
        }
    }
}

/**
 * Gives a notification's answer, or shows its whole request to answer, once
 * the app lock, if it applies, has confirmed the person. It shows nothing
 * itself but that prompt and the request, over whatever the person is doing;
 * dismissing either answers nothing.
 */
class AnswerActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        // What the person is doing shows behind the system bars too.
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        val given = NotificationAnswers.given(intent)
        val answer = given ?: NotificationAnswers.reviewed(intent)
        if (answer == null) {
            finish()
            return
        }
        setContent { Confirm(answer, review = given == null) }
    }

    @Composable
    private fun Confirm(answer: NotifiedAnswer, review: Boolean) {
        val lock = graph.lock
        var asked by remember { mutableStateOf(false) }
        var reviewing by remember { mutableStateOf<AgentNotifications.Asked?>(null) }
        val prompt = rememberUnlockPrompt { outcome ->
            lock.promptEnded(confirmed = outcome == PromptOutcome.Confirmed)
            when (outcome) {
                PromptOutcome.Confirmed -> lock.unlocked()
                PromptOutcome.NoCredential -> lock.recheck()
                PromptOutcome.Dismissed -> finish()
                is PromptOutcome.Failed -> {
                    graph.agentNotifications.notTaken(answer, "Nothing was answered. ${outcome.message}")
                    finish()
                }
            }
        }
        var unlocked by remember { mutableStateOf(false) }
        LaunchedEffect(Unit) {
            unlocked = NotificationAnswers.unlocked(applicationContext)
            if (!unlocked) {
                if (!review) graph.agentNotifications.notTaken(answer, NotificationAnswers.STILL_LOCKED)
                finish()
            }
        }
        val changed by lock.gate.collectAsStateWithLifecycle()
        LifecycleResumeEffect(changed, unlocked) {
            if (!unlocked || isFinishing) return@LifecycleResumeEffect onPauseOrDispose {}
            // Read here, not from what was drawn: starting this activity is
            // what brings the app to the foreground and may lock it.
            when (lock.gate.value) {
                Gate.Open -> if (review) {
                    reviewing = reviewing ?: graph.agentNotifications.asked(answer.computer, answer.session, answer.token)
                    if (reviewing == null) noLongerAsked()
                } else {
                    give(answer)
                }
                Gate.Locked -> if (!asked) {
                    asked = true
                    lock.promptStarted()
                    prompt(
                        if (review) {
                            unlockRequest("Review request", "Confirm it's you to see what your agent asks.")
                        } else {
                            unlockRequest(answer.answer.label.ifBlank { "Answer" }, "Confirm it's you to answer your agent.")
                        },
                    )
                }
                // The app says why it can't ask, and lets the person in.
                Gate.NoScreenLock -> open(answer)
            }
            onPauseOrDispose {}
        }
        reviewing?.let { shown ->
            // Left, as for another app, it goes: its notification still
            // offers it, and coming back later may take the app lock again.
            LifecycleStartEffect(shown) { onStopOrDispose { finish() } }
            CagentsTheme {
                ReviewRequest(shown, onAnswer = ::give, onOpen = { open(answer) }, onDismiss = ::finish)
            }
        }
    }

    private fun give(answer: NotifiedAnswer) {
        when (NotificationAnswers.give(applicationContext, answer)) {
            AgentNotifications.Tapped.Taken -> finish()
            AgentNotifications.Tapped.AlreadyAnswering -> finish("Another answer is already on its way.")
            AgentNotifications.Tapped.NoLongerAsked -> noLongerAsked()
        }
    }

    private fun noLongerAsked() = finish("Your agent no longer waits for this answer.")

    private fun finish(why: String) {
        Toast.makeText(applicationContext, why, Toast.LENGTH_SHORT).show()
        finish()
    }

    private fun open(answer: NotifiedAnswer) {
        startActivity(
            OpenConversationActivity.intent(applicationContext, answer.computer, answer.session)
                // In the app's own task: this one is empty and hidden from Recents.
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
        )
        finish()
    }
}
