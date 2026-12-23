package dev.cagents.mobile.android.ui

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftKeeper
import dev.cagents.mobile.android.data.Drafts
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.cancel
import kotlinx.coroutines.job
import kotlinx.coroutines.launch

/**
 * The message being written to go on with one saved conversation, kept on
 * the phone as a conversation's draft is, so that closing its sheet, or
 * Android ending the app, loses nothing.
 */
internal class ResumeMessage(drafts: Drafts, val computer: String, val conversation: String, scope: CoroutineScope) {
    var input by mutableStateOf(TextFieldValue())
    val text: String get() = input.text

    /** Whether the message kept before has been read back. Until then the field waits, so nothing typed is lost to it. */
    var restored by mutableStateOf(false)
        private set

    /** Lasts as long as the sheet is open. */
    private val sheet = CoroutineScope(scope.coroutineContext + Job(scope.coroutineContext.job))
    private val keeper = DraftKeeper(drafts, computer, draftOf(conversation), scope, listening = sheet)

    init {
        // It started the agent: no longer a message to send, though the sheet is still open.
        sheet.launch { keeper.deliveries.collect { sent -> if (Draft(text) == sent) input = TextFieldValue() } }
        sheet.launch {
            val kept = keeper.restore()
            input = TextFieldValue(kept.text, TextRange(kept.text.length))
            restored = true
            snapshotFlow { Draft(text) }.collect(keeper::edited)
        }
    }

    /** Writes the message now rather than once typing pauses. */
    fun keep() {
        if (restored) keeper.keep(Draft(text))
    }

    fun close() {
        keep()
        sheet.cancel()
    }
}

/** What a message to go on with a saved conversation is kept as, beside the conversations' own drafts. */
private fun draftOf(conversation: String) = "saved/$conversation"

/** The messages written to go on with saved conversations and not sent. Call it from one thread, the main one. */
internal class ResumeMessages(
    private val drafts: Drafts,
    private val scope: CoroutineScope,
    /** The computer the phone is set up for. */
    private val computer: () -> String,
) {
    private var shown: ResumeMessage? = null

    /** By conversation, the message whose answer was lost, so that it may have started an agent. */
    private val unanswered = mutableMapOf<String, String>()

    /** The message to go on with [conversation]: the same one until its sheet closes. */
    fun open(conversation: String): ResumeMessage {
        shown?.takeIf { it.conversation == conversation && it.computer == computer() }?.let { return it }
        close()
        return ResumeMessage(drafts, computer(), conversation, scope).also { shown = it }
    }

    /** The sheet closed: a message not sent is there the next time. */
    fun close() {
        shown?.close()
        shown = null
    }

    /**
     * [conversation] is open in [session], which the person goes to: a
     * message not sent goes on as the draft there. One that may have been
     * sent stays behind, not to be sent a second time.
     */
    fun opened(conversation: String, session: String) {
        close()
        drafts.move(computer(), draftOf(conversation), session, except = unanswered[conversation]?.let { Draft(it) })
    }

    /** [message] started an agent on [computer] that goes on with [conversation]. */
    fun delivered(computer: String, conversation: String, message: String) {
        unanswered -= conversation
        drafts.delivered(computer, draftOf(conversation), Draft(message))
    }

    /** The answer to [message] was lost: it may have started an agent. */
    fun unsure(conversation: String, message: String) {
        unanswered[conversation] = message
    }
}
