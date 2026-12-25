package dev.cagents.mobile.android.ui

import androidx.compose.runtime.snapshotFlow
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

internal const val LEFT_ANSWER_IN_BOX = "This was already answered. What you typed is in the message box."
internal const val LEFT_ANSWER_KEPT = "This was already answered. What you typed is kept."

/**
 * What the person typed towards a question or a refusal that was settled on
 * another device, or gone with its turn, before they sent it. It goes to the
 * chat's message box, or where that holds something, waits to be added to it.
 */
internal class LeftAnswers(
    private val scope: CoroutineScope,
    private val drafts: OpenChatDrafts,
    private val computer: () -> String,
    private val say: (String) -> Unit,
) {
    private val _waiting = MutableStateFlow<Map<String, String>>(emptyMap())

    /** What waits to be added to a message, by session. */
    val waiting: StateFlow<Map<String, String>> = _waiting.asStateFlow()

    /** [typed] was for a question of [session] that is gone. */
    fun leave(session: String, typed: String) = withDraft(session) { draft ->
        if (draft.draft.isEmpty) {
            draft.add(typed)
            say(LEFT_ANSWER_IN_BOX)
        } else {
            keep(session, typed)
        }
    }

    /** Adds what waits for [session] to its message. */
    fun bringBack(session: String) = withDraft(session) { draft ->
        val typed = _waiting.value[session] ?: return@withDraft
        _waiting.update { it - session }
        draft.add(typed)
    }

    /** [from] goes on as [to]. */
    fun moved(from: String, to: String) {
        val typed = _waiting.value[from] ?: return
        _waiting.update { it - from }
        keep(to, typed)
    }

    private fun keep(session: String, typed: String) =
        _waiting.update { it + (session to listOfNotNull(it[session], typed).joinToString("\n\n")) }

    /** Runs [use] on the message box of [session] once it has what the phone kept, also when no screen shows it. */
    private fun withDraft(session: String, use: (ChatDraft) -> Unit) {
        val computer = computer()
        val draft = drafts.open(computer, session)
        scope.launch {
            try {
                snapshotFlow { draft.restored }.first { it }
                use(draft)
            } finally {
                drafts.close(computer, session)
            }
        }
    }
}
