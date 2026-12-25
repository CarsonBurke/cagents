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
import dev.cagents.mobile.client.Conversation
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.launch

/**
 * What the message box of [session] has, in every screen that shows it: the
 * words, and the photos and files going with them. It is kept on the phone,
 * after the message on its way until the computer has that. [scope] lasts as
 * long as any of those screens; see [OpenChatDrafts].
 */
internal class ChatDraft(
    private val outgoing: OutgoingMessages,
    drafts: Drafts,
    computer: String,
    private val session: String,
    scope: CoroutineScope,
) : WritingScreen {
    var input by mutableStateOf(TextFieldValue())
    val text: String get() = input.text

    /** Whether the draft kept before has been read back. Until then the field waits, so nothing typed is lost to it. */
    var restored by mutableStateOf(false)
        private set

    /** The photos and files going with the next message. */
    val attached = Attachments(drafts, scope, restored = { restored })

    /** Each screen's, run before the words change other than by the person's hand, as to stop dictating into them. */
    val onReplace = mutableListOf<() -> Unit>()

    val draft: Draft get() = Draft(text, attached.images, files = attached.files)

    /** What the phone keeps: the message on its way, then what is in the box. */
    private val kept: Draft get() = outgoing.going(session)?.draft?.followedBy(draft) ?: draft
    private val keeper = DraftKeeper(drafts, computer, session, scope)

    init {
        outgoing.opened(session, this)
        scope.launch {
            val before = keeper.restore()
            val unsent = outgoing.going(session)?.let { before.after(it.draft) } ?: before
            if (text.isEmpty()) input = TextFieldValue(unsent.text, TextRange(unsent.text.length))
            attached.restore(unsent)
            restored = true
            snapshotFlow { kept }.collect(keeper::edited)
        }
    }

    /**
     * What is here is on its way to the chat, which stands as [conversation],
     * and leaves the box, written first to send again from should the app end
     * meanwhile. Null when another message is on its way.
     */
    fun begin(conversation: Conversation?): Draft? {
        val sent = draft
        if (!outgoing.begin(session, sent, conversation)) return null
        // It was about what goes with this message, which the person sends without it.
        attached.dismissError()
        return sent
    }

    /** [sent] was [delivered] or not, also once this screen has gone: then it is taken off the draft kept as it went. */
    fun ended(sent: Draft, delivered: Boolean) {
        if (delivered) keeper.delivered(sent)
        outgoing.ended(session, delivered)
    }

    /** Adds [words] after what is in the box, a blank line between them, and has the caret behind them. */
    fun add(words: String) {
        onReplace.forEach { it() }
        val all = draft.followedBy(Draft(words)).text
        input = TextFieldValue(all, TextRange(all.length))
        keep()
    }

    override fun takeOff(sent: Draft) {
        replace(draft.after(sent) ?: return)
        keep()
    }

    override fun putBack(unsent: Draft) {
        // Until then it is still to come, from the phone.
        if (!restored) return
        if (!unsent.isEmpty) replace(unsent.followedBy(draft))
        // Now, so no write due lingers as the draft.
        keep()
    }

    /** Has [draft] in the box, which gained or lost what comes first: the caret stays by the words it was at. */
    private fun replace(draft: Draft) {
        onReplace.forEach { it() }
        val by = draft.text.length - text.length
        fun moved(at: Int) = (at + by).coerceIn(0, draft.text.length)
        input = TextFieldValue(draft.text, TextRange(moved(input.selection.start), moved(input.selection.end)))
        attached.replace(draft)
    }

    /** Writes the draft now rather than once typing pauses. */
    fun keep() = keeper.keep(kept)

    /** The last screen goes. */
    fun close() {
        keep()
        outgoing.closed(session, this)
    }
}
