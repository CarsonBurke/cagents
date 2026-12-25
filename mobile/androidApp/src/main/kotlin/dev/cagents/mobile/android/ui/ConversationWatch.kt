package dev.cagents.mobile.android.ui

import android.content.Context
import android.net.Uri
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.cagents.mobile.android.Shared
import dev.cagents.mobile.android.data.Draft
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
internal class ConversationWatch(private val vm: MainViewModel, private val session: String) : ViewModel() {
    /** The computer it was opened on, whose draft this stays even if the phone shows another meanwhile. */
    private val computer = vm.settings.value.computer
    private val written = vm.chatDrafts.open(computer, session)

    var input by written::input
    val text: String get() = written.text

    /** The photos and files going with the next message. */
    val attached: Attachments get() = written.attached

    /** Whether the draft kept before has been read back; see [ChatDraft.restored]. */
    val restored: Boolean get() = written.restored

    /** See [ChatDraft.onReplace]. */
    var onReplace: () -> Unit = {}
    private val replacing = { onReplace() }

    /** Whether a message is on its way, from here or from another screen of this conversation. */
    val sending: Boolean get() = vm.outgoing.going(session) != null

    /** Whether what the person has here to send begins with [message]. */
    suspend fun holds(message: SentMessage): Boolean {
        val draft = written.draft
        return withContext(Dispatchers.Default) { message.partOf(draft) != null }
    }

    /** How it goes on once it ran out of usage. */
    val limitWaits = vm.limitWaits(session)

    private val keeping: Pair<String, () -> Unit> = session to ::keep

    init {
        vm.openConversation(session)
        vm.openDrafts += keeping
        written.onReplace += replacing
    }

    /** What the message box has opened, while it is open. */
    var sheet by mutableStateOf<ChatSheet?>(null)

    /** Whether the composer's field is to take focus, as after choosing "Commands" or a photo, until it has. */
    var wantsFocus by mutableStateOf(false)
        private set

    fun focusField() {
        wantsFocus = true
    }

    fun focused() {
        wantsFocus = false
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
            val all = written.draft.followedBy(Draft(shared.text)).text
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
        val draft = written.begin(vm.conversation(session)) ?: return
        val progress = { filesSent: Float? -> vm.outgoing.progress(session, filesSent) }
        val sending = vm.send(computer, session, draft, mode, again, progress) { how ->
            if (how is Sending.Doubted) doubt = Doubt(how.key, mode)
            written.ended(draft, delivered = how == Sending.Delivered)
        }
        vm.outgoing.stoppedBy(session, sending)
    }

    /** Writes the draft now rather than once typing pauses. */
    fun keep() = written.keep()

    override fun onCleared() {
        written.onReplace -= replacing
        vm.chatDrafts.close(computer, session)
        vm.openDrafts -= keeping
        vm.closeConversation(session)
    }
}
