package dev.cagents.mobile.android.ui

import androidx.compose.runtime.snapshotFlow
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

/** Where what was typed towards a question that is gone is now. */
internal enum class LeftPlace(val says: String) {
    /** In the message box in front of the person. */
    Here("What you typed is here."),

    /** Beside that message box, which holds a message of its own. */
    Beside("What you typed is kept."),

    /** With a chat whose message box isn't in front of them. */
    Chat("What you typed is kept with its chat."),
}

/** Says, as the desktop does, that a question went before its answer did, and where what was typed is. */
internal fun leftAnswerNote(inDoubt: Boolean, place: LeftPlace): String {
    val gone = if (inDoubt) "The question you answered is no longer open, and your answer may have reached the agent." else "The question you were answering is no longer open."
    return "$gone ${place.says}"
}

/**
 * What the person typed towards a question or a refusal that was settled on
 * another device, or gone with its turn, before they sent it. It goes to the
 * chat's message box, or where that holds something, waits to be added to it.
 */
internal class LeftAnswers(
    private val scope: CoroutineScope,
    private val drafts: OpenChatDrafts,
    private val computer: () -> String,
    /** The id a session goes by now. */
    private val now: (String) -> String,
    private val say: (String) -> Unit,
) {
    private val _waiting = MutableStateFlow<Map<String, LeftAnswer>>(emptyMap())

    /** What waits to be added to a message, by session. */
    val waiting: StateFlow<Map<String, LeftAnswer>> = _waiting.asStateFlow()

    /** [left] was for a question of [session] that is gone; [boxShows] when the person has its message box in front of them. */
    fun leave(session: String, left: LeftAnswer, boxShows: Boolean) = withDraft(session) { chat, draft ->
        val free = draft.draft.isEmpty
        if (free) draft.add(left.text) else keep(chat, left)
        // Beside a message box that shows, a notice says what waits for it.
        if (free || !boxShows) say(leftAnswerNote(left.inDoubt, if (boxShows) LeftPlace.Here else LeftPlace.Chat))
    }

    /** Adds what waits for [session] to its message. */
    fun bringBack(session: String) = withDraft(session) { chat, draft ->
        val left = _waiting.value[chat] ?: return@withDraft
        _waiting.update { it - chat }
        draft.add(left.text)
    }

    /** [from] goes on as [to]. */
    fun moved(from: String, to: String) {
        val left = _waiting.value[from] ?: return
        _waiting.update { it - from }
        keep(to, left)
    }

    private fun keep(session: String, left: LeftAnswer) = _waiting.update { waiting ->
        val before = waiting[session] ?: return@update waiting + (session to left)
        waiting + (session to LeftAnswer("${before.text}\n\n${left.text}", before.inDoubt || left.inDoubt))
    }

    /**
     * Runs [use] on the message box of [session] once it has what the phone
     * kept, also when no screen shows it, and under the id it goes by then.
     */
    private fun withDraft(session: String, use: (chat: String, ChatDraft) -> Unit) {
        val computer = computer()
        scope.launch {
            var done = false
            while (!done) {
                val chat = now(session)
                val draft = drafts.open(computer, chat)
                try {
                    snapshotFlow { draft.restored }.first { it }
                    if (now(session) == chat) {
                        use(chat, draft)
                        done = true
                    }
                } finally {
                    drafts.close(computer, chat)
                }
            }
        }
    }
}
