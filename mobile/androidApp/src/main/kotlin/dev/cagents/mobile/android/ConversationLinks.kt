package dev.cagents.mobile.android

import android.app.Activity
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import dev.cagents.mobile.android.data.ConnectionSettings
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/**
 * A conversation, or what waits for the person, that the app asked to show,
 * such as from a notification it posted, until it is shown.
 *
 * Only the app itself can ask: [OpenConversationActivity] isn't exported,
 * and it hands the session over here, in process, rather than in the
 * launcher activity's intent, which any app can start with any extras.
 *
 * A link names the computer too, by [ConnectionSettings.computerId]: one
 * from a notification about a computer since removed from the phone opens
 * nothing, since a session ID means nothing on another computer.
 */
class ConversationLinks(private val known: (computer: String) -> Boolean) {
    /** [session] on [computer], a computer ID, or without one what waits for the person. */
    data class Requested(val computer: String, val session: String?)

    private val _requested = MutableStateFlow<Requested?>(null)
    val requested: StateFlow<Requested?> = _requested.asStateFlow()

    /** Asks to show [session] on [computer], a computer ID, if the phone still has that computer. */
    fun request(computer: String, session: String) {
        if (session.isNotBlank() && known(computer)) _requested.value = Requested(computer, session)
    }

    /** Asks to show what waits for the person, for a notification about [computer] that doesn't say which agent it is. */
    fun requestAttention(computer: String) {
        if (known(computer)) _requested.value = Requested(computer, null)
    }

    /** The requested conversation is showing; a later one may be asked for. */
    fun opened(shown: Requested) {
        _requested.compareAndSet(shown, null)
    }

    companion object {
        /**
         * What a notification about [session] on [computer], a computer ID,
         * opens. Immutable, and aimed at the app's own unexported activity,
         * so whoever holds it can only open that one conversation.
         */
        fun pendingIntent(context: Context, computer: String, session: String): PendingIntent = PendingIntent.getActivity(
            context,
            requestCode(computer, session),
            OpenConversationActivity.intent(context, computer, session),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )

        /** What a notification that only says an agent on [computer] needs the person opens; see [pendingIntent]. */
        fun attentionIntent(context: Context, computer: String): PendingIntent = PendingIntent.getActivity(
            context,
            requestCode(computer, ""),
            OpenConversationActivity.attention(context, computer),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )

        /** Each session's own, so no two notifications' intents share one. */
        fun requestCode(computer: String, session: String): Int = "$computer/$session".hashCode()
    }
}

/**
 * Opens a conversation, or what waits for the person, for the app's own intents, then gets out of the way.
 * It isn't exported, so other apps can't start it; see [ConversationLinks].
 */
class OpenConversationActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // Reopened from Recents, the intent is the old one; don't act on it again.
        if (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY == 0) {
            val computer = intent.getStringExtra(EXTRA_COMPUTER)
            val session = intent.getStringExtra(EXTRA_SESSION)
            when {
                computer == null -> Unit
                session != null -> graph.conversationLinks.request(computer, session)
                else -> graph.conversationLinks.requestAttention(computer)
            }
        }
        startActivity(
            Intent(this, MainActivity::class.java)
                .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP),
        )
        finish()
    }

    companion object {
        /** The computer it is on, by [ConnectionSettings.computerId]. */
        const val EXTRA_COMPUTER = "dev.cagents.mobile.extra.COMPUTER"

        /** The session whose conversation to open; without one, what waits for the person. */
        const val EXTRA_SESSION = "dev.cagents.mobile.extra.SESSION"

        /** Opens [session]'s conversation on [computer], a computer ID. */
        fun intent(context: Context, computer: String, session: String): Intent =
            Intent(context, OpenConversationActivity::class.java)
                // Tells each session's PendingIntent apart, as extras don't.
                .setData(Uri.Builder().scheme("cagents-session").authority(computer).appendPath(session).build())
                .putExtra(EXTRA_COMPUTER, computer)
                .putExtra(EXTRA_SESSION, session)

        /** Opens what waits for the person, for a notification about [computer], a computer ID. */
        fun attention(context: Context, computer: String): Intent =
            Intent(context, OpenConversationActivity::class.java)
                .setData(Uri.Builder().scheme("cagents-attention").authority(computer).build())
                .putExtra(EXTRA_COMPUTER, computer)
    }
}
