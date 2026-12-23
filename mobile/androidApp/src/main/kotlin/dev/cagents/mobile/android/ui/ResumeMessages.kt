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
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.protocol.ErrorCode
import kotlinx.coroutines.CancellationException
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
internal class ResumeMessage(
    drafts: Drafts,
    val computer: String,
    val conversation: String,
    scope: CoroutineScope,
    /** By computer and conversation, what went out and may have arrived. */
    private val sent: MutableMap<Pair<String, String>, Draft>,
) {
    var input by mutableStateOf(TextFieldValue())
    val text: String get() = input.text

    /** Whether the message as it stands went out and may have arrived. */
    val mayBeSent: Boolean get() = draft().sentAs != null

    /** Whether the message kept before has been read back. Until then the field waits, so nothing typed is lost to it. */
    var restored by mutableStateOf(false)
        private set

    /** Lasts as long as the sheet is open. */
    private val sheet = CoroutineScope(scope.coroutineContext + Job(scope.coroutineContext.job))
    private val keeper = DraftKeeper(drafts, computer, draftOf(conversation), scope, listening = sheet)

    init {
        sheet.launch {
            val kept = keeper.restore()
            if (kept.sentAs != null) sent.getOrPut(computer to conversation) { kept }
            input = TextFieldValue(kept.text, TextRange(kept.text.length))
            restored = true
            snapshotFlow { text }.collect { keeper.edited(draft()) }
        }
    }

    private fun draft() = sent[computer to conversation]?.takeIf { it.text == text } ?: Draft(text)

    /** Writes the message now rather than once typing pauses. */
    fun keep() {
        if (restored) keeper.keep(draft())
    }

    fun close() {
        keep()
        sheet.cancel()
    }
}

/** What a message to go on with a saved conversation is kept as, beside the conversations' own drafts. */
private fun draftOf(conversation: String) = "saved/$conversation"

/** Whether what was asked for may have been done, its answer lost. */
internal fun mayHaveStarted(e: Exception): Boolean =
    (e is ConnectionLost && !e.unsent) || (e is RequestFailed && e.code == ErrorCode.OutcomeUnknown)

/** The messages written to go on with saved conversations and not sent. Call it from one thread, the main one. */
internal class ResumeMessages(
    private val drafts: Drafts,
    private val scope: CoroutineScope,
    private val newKey: () -> String,
    /** The computer the phone is set up for. */
    private val computer: () -> String,
) {
    private var shown: ResumeMessage? = null

    /** By computer and conversation, what went out and may have started an agent, with the key it went out under. */
    private val sent = mutableMapOf<Pair<String, String>, Draft>()

    /** The message to go on with [conversation]: the same one until its sheet closes. */
    fun open(conversation: String): ResumeMessage {
        shown?.takeIf { it.conversation == conversation && it.computer == computer() }?.let { return it }
        close()
        return ResumeMessage(drafts, computer(), conversation, scope, sent).also { shown = it }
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
        drafts.move(computer(), draftOf(conversation), session)
    }

    /** As [opened]; whether a message stayed behind, for the person to read before they go there. */
    suspend fun staysBehind(conversation: String, session: String): Boolean {
        opened(conversation, session)
        return drafts.load(computer(), draftOf(conversation)) != null
    }

    /**
     * Has [start] go on with [conversation] from [message]. The key it goes
     * out under is kept with it first, so that while its answer is missing,
     * the app being ended included, the same message goes out again only
     * under the same key, and the computer answers for the agent it may have
     * started then. Refused, or started and failed, the next is another start.
     */
    suspend fun <T> send(conversation: String, message: String, start: suspend (key: String) -> T): T {
        val computer = computer()
        val of = computer to conversation
        val earlier = sent[of]?.takeIf { it.text == message }
        val key = earlier?.sentAs ?: newKey()
        val going = Draft(message, sentAs = key)
        sent[of] = going
        drafts.save(computer, draftOf(conversation), going)
        drafts.written()
        val answer = try {
            start(key)
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            // A refusal says nothing about an earlier try whose answer was lost.
            val refused = earlier == null && !mayHaveStarted(e)
            if (refused || (e is RequestFailed && e.code == ErrorCode.StartFailed)) {
                sent -= of
                drafts.save(computer, draftOf(conversation), Draft(message))
            }
            throw e
        }
        sent -= of
        // No longer a message to send, though its sheet may still be open.
        shown?.takeIf { it.computer == computer && it.conversation == conversation && it.text == message }?.input = TextFieldValue()
        drafts.delivered(computer, draftOf(conversation), going)
        return answer
    }
}
