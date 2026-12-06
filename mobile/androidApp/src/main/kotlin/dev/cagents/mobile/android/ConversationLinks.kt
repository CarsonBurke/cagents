package dev.cagents.mobile.android

import android.app.Activity
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/**
 * A conversation the app asked to show, such as from a notification it
 * posted, until it is shown.
 *
 * Only the app itself can ask: [OpenConversationActivity] isn't exported,
 * and it hands the session over here, in process, rather than in the
 * launcher activity's intent, which any app can start with any extras.
 */
class ConversationLinks {
    private val _requested = MutableStateFlow<String?>(null)
    val requested: StateFlow<String?> = _requested.asStateFlow()

    fun request(session: String) {
        if (session.isNotBlank()) _requested.value = session
    }

    /** The requested conversation is showing; a later one may be asked for. */
    fun opened(session: String) {
        _requested.compareAndSet(session, null)
    }

    companion object {
        /**
         * What a notification about [session] opens. Immutable, and aimed at
         * the app's own unexported activity, so whoever holds it can only
         * open that one conversation.
         */
        fun pendingIntent(context: Context, session: String): PendingIntent = PendingIntent.getActivity(
            context,
            0,
            Intent(context, OpenConversationActivity::class.java)
                // Tells each session's PendingIntent apart, as extras don't.
                .setData(Uri.fromParts("cagents-session", session, null))
                .putExtra(OpenConversationActivity.EXTRA_SESSION, session),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
    }
}

/**
 * Opens a conversation for the app's own intents, then gets out of the way.
 * It isn't exported, so other apps can't start it; see [ConversationLinks].
 */
class OpenConversationActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // Reopened from Recents, the intent is the old one; don't act on it again.
        if (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY == 0) {
            intent.getStringExtra(EXTRA_SESSION)?.let(graph.conversationLinks::request)
        }
        startActivity(
            Intent(this, MainActivity::class.java)
                .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP),
        )
        finish()
    }

    companion object {
        /** The session whose conversation to open. */
        const val EXTRA_SESSION = "dev.cagents.mobile.extra.SESSION"
    }
}
