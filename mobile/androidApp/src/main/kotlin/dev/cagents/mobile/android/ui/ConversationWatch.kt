package dev.cagents.mobile.android.ui

import android.content.Context
import android.net.Uri
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.cagents.mobile.android.Shared
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftKeeper
import dev.cagents.mobile.android.data.SentMessage
import dev.cagents.mobile.protocol.SendMode
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * Follows one conversation from when its screen opens until it leaves the
 * back stack, and holds what the person is writing to it: its words and the
 * photos and files going with them. That draft is kept on the phone, so it is there
 * again after leaving the conversation or Android ending the app. A message
 * on its way is kept ahead of it until the computer has it.
 */
internal class ConversationWatch(private val vm: MainViewModel, private val session: String) : ViewModel(), WritingScreen {
    var input by mutableStateOf(TextFieldValue())
    val text: String get() = input.text

    /** The photos and files going with the next message. */
    val attached = Attachments(vm.drafts, viewModelScope, restored = { restored })

    /** Whether a message is on its way, from here or from another screen of this conversation. */
    val sending: Boolean get() = vm.outgoing.going(session) != null

    private val draft: Draft get() = Draft(text, attached.images, files = attached.files)

    /** What the phone keeps: the message on its way, then what is in the box. */
    private val kept: Draft get() = vm.outgoing.going(session)?.draft?.followedBy(draft) ?: draft

    /** Whether what the person has here to send begins with [message]. */
    suspend fun holds(message: SentMessage): Boolean {
        val draft = this.draft
        return withContext(Dispatchers.Default) { message.partOf(draft) != null }
    }

    /** Whether the draft kept before has been read back. Until then the field waits, so nothing typed is lost to it. */
    var restored by mutableStateOf(false)
        private set

    /** How it goes on once it ran out of usage. */
    val limitWaits = vm.limitWaits(session)

    /** The computer it was opened on, whose draft this stays even if the phone shows another meanwhile. */
    private val computer = vm.settings.value.computer
    private val keeper = DraftKeeper(vm.drafts, computer, session, viewModelScope)

    private val keeping: Pair<String, () -> Unit> = session to ::keep

    init {
        vm.openConversation(session)
        vm.outgoing.opened(session, this)
        vm.openDrafts += keeping
        viewModelScope.launch {
            val before = keeper.restore()
            val unsent = vm.outgoing.going(session)?.let { before.after(it.draft) } ?: before
            if (text.isEmpty()) input = TextFieldValue(unsent.text, TextRange(unsent.text.length))
            attached.restore(unsent)
            restored = true
            snapshotFlow { kept }.collect(keeper::edited)
        }
    }

    /** What the message box has opened, while it is open. */
    var sheet by mutableStateOf<ChatSheet?>(null)

    /** Asks the composer's field for focus, as choosing "Commands" does; counts requests. */
    var focusRequests by mutableIntStateOf(0)
        private set

    fun focusField() {
        focusRequests++
    }

    /** Whether the draft is to show although a decision waits, since something was just added to it. */
    var showDraft by mutableStateOf(false)

    /**
     * Adds what other apps shared for this chat to the draft: the words after
     * any there, and the files as [attachFiles] does. Until it is added it
     * waits, also for the chat to show again.
     */
    fun addShared(context: Context, photoLimit: Int) {
        viewModelScope.launch {
            snapshotFlow { restored }.first { it }
            vm.takeShared(session).forEach {
                add(context, it, photoLimit)
                showDraft = true
            }
        }
    }

    private fun add(context: Context, shared: Shared, photoLimit: Int) {
        if (shared.text.isNotEmpty()) {
            val all = draft.followedBy(Draft(shared.text)).text
            input = TextFieldValue(all, TextRange(all.length))
        }
        keep()
        attached.addFiles(context, shared.files.map(Uri::parse), photoLimit) { rest ->
            vm.keepShared(session, Shared(files = rest.map(Uri::toString)))
        }
    }

    /** A message that may have been sent before, by its key, which the person asked to send in [mode]. */
    class Doubt(val key: String, val mode: SendMode)

    /** What the person has yet to decide on sending again. */
    var doubt by mutableStateOf<Doubt?>(null)
        private set

    fun dontSendAgain() {
        doubt = null
    }

    /** Sends what [doubt] is about, which the person chose knowing that it may arrive twice. */
    fun sendAgain() {
        val doubt = doubt ?: return
        this.doubt = null
        send(doubt.mode, again = doubt.key)
    }

    /**
     * Sends the draft in [mode]. It leaves the box at once, for the chat to
     * show, and comes back to it if it can't be sent. The computer decides,
     * as the desktop does, whether it runs a command.
     * One that may have been sent before becomes a [doubt] instead, unless
     * the person chose to send it [again], by its key.
     */
    fun send(mode: SendMode, again: String? = null) {
        val draft = this.draft
        // Written as it leaves the box, to send again from should the app end meanwhile.
        if (!vm.outgoing.begin(session, draft, vm.conversation(session))) return
        // It was about what goes with this message, which the person sends without it.
        attached.dismissError()
        val progress = { filesSent: Float? -> vm.outgoing.progress(session, filesSent) }
        val sending = vm.send(computer, session, draft, mode, again, progress) { how ->
            val delivered = how == Sending.Delivered
            if (how is Sending.Doubted) doubt = Doubt(how.key, mode)
            // Also once this screen has gone: it is taken off the draft kept as it went.
            if (delivered) keeper.delivered(draft)
            vm.outgoing.ended(session, delivered)
        }
        vm.outgoing.stoppedBy(session, sending)
    }

    /** Runs before the box's words change other than by the person's hand, as to stop dictating into them. */
    var onReplace: () -> Unit = {}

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
        onReplace()
        val by = draft.text.length - text.length
        fun moved(at: Int) = (at + by).coerceIn(0, draft.text.length)
        input = TextFieldValue(draft.text, TextRange(moved(input.selection.start), moved(input.selection.end)))
        attached.replace(draft)
    }

    /** Writes the draft now rather than once typing pauses. */
    fun keep() = keeper.keep(kept)

    override fun onCleared() {
        keep()
        vm.outgoing.closed(session, this)
        vm.openDrafts -= keeping
        vm.closeConversation(session)
    }
}
