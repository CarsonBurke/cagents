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
 * again after leaving the conversation or Android ending the app.
 */
internal class ConversationWatch(private val vm: MainViewModel, private val session: String) : ViewModel() {
    var input by mutableStateOf(TextFieldValue())
    val text: String get() = input.text

    /** The photos and files going with the next message. */
    val attached = Attachments(vm.drafts, viewModelScope, restored = { restored })

    /** Whether a message is on its way, from here or from a screen of this conversation gone since. */
    val sending: Boolean get() = vm.outgoing.sending(session)

    /** How much of the message's files the computer has, from 0 to 1, while they go ahead of the message. */
    val filesSent: Float? get() = vm.outgoing.filesSent(session)

    private val draft: Draft get() = Draft(text, attached.images, files = attached.files)

    /** Whether [message] is what the person has here to send, unchanged since. */
    suspend fun holds(message: SentMessage): Boolean {
        val draft = this.draft
        return withContext(Dispatchers.Default) { message.isOf(draft) }
    }

    /** Whether the draft kept before has been read back. Until then the field waits, so nothing typed is lost to it. */
    var restored by mutableStateOf(false)
        private set

    /** How it goes on once it ran out of usage. */
    val limitWaits = vm.limitWaits(session)

    /** The computer it was opened on, whose draft this stays even if the phone shows another meanwhile. */
    private val computer = vm.settings.value.computer
    private val keeper = DraftKeeper(vm.drafts, computer, session, viewModelScope)

    private val delivered: (Draft) -> Unit = { takeOff(it) }

    private val keeping: Pair<String, () -> Unit> = session to ::keep

    init {
        vm.openConversation(session)
        vm.outgoing.opened(session, delivered)
        vm.openDrafts += keeping
        // Sent from a screen of this conversation gone since: no longer a draft here either.
        viewModelScope.launch {
            keeper.deliveries.collect { sent -> if (draft == sent) cleared() }
        }
        viewModelScope.launch {
            val kept = keeper.restore()
            if (text.isEmpty()) input = TextFieldValue(kept.text, TextRange(kept.text.length))
            attached.restore(kept)
            restored = true
            snapshotFlow { draft }.collect(keeper::edited)
        }
    }

    /** Where the conversation's sheet was opened from, while it is open. */
    var sheet by mutableStateOf<SheetFrom?>(null)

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
     * any there, and the files as [attachFiles] does. A message on its way
     * goes first, as it was, so what is added isn't taken for part of it.
     * Until it is added it waits, also for the chat to show again.
     */
    fun addShared(context: Context, photoLimit: Int) {
        viewModelScope.launch {
            snapshotFlow { restored && !sending }.first { it }
            vm.takeShared(session).forEach {
                add(context, it, photoLimit)
                showDraft = true
            }
        }
    }

    private fun add(context: Context, shared: Shared, photoLimit: Int) {
        if (shared.text.isNotEmpty()) {
            val all = listOf(text.trimEnd(), shared.text).filter(String::isNotEmpty).joinToString("\n\n")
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
    fun sendAgain(done: (Boolean) -> Unit) {
        val doubt = doubt ?: return
        this.doubt = null
        send(doubt.mode, again = doubt.key, done)
    }

    /**
     * Sends the draft in [mode]; [done] says whether the computer has it.
     * The computer decides, as the desktop does, whether it runs a command.
     * One that may have been sent before becomes a [doubt] instead, unless
     * the person chose to send it [again], by its key.
     */
    fun send(mode: SendMode, again: String? = null, done: (Boolean) -> Unit) {
        val draft = this.draft
        if (!vm.outgoing.begin(session, draft)) return done(false)
        // It was about what goes with this message, which the person sends without it.
        attached.dismissError()
        val ended = { how: Sending ->
            val delivered = how == Sending.Delivered
            if (how is Sending.Doubted) doubt = Doubt(how.key, mode)
            // Also once this screen has gone: the draft kept as it went is forgotten.
            if (delivered) keeper.delivered(draft)
            vm.outgoing.ended(session, delivered)
            done(delivered)
        }
        // Written before it goes, to send again from should the app end meanwhile.
        keep()
        val progress = { filesSent: Float? -> vm.outgoing.progress(session, filesSent) }
        vm.outgoing.stoppedBy(session, vm.send(computer, session, draft, mode, again, progress, held = { this.draft == draft }, ended))
    }

    /** Stops sending while the files are still on their way, before the message goes; the draft stays. */
    fun cancelSending() = vm.stopSending(session)

    /** Takes [sent], which the computer has, off the draft. What was written or added since stays for the next message. */
    private fun takeOff(sent: Draft) {
        if (text == sent.text) input = TextFieldValue()
        attached.takeOff(sent)
        // Now, so neither an earlier pause's write nor one due lingers as the draft.
        keep()
    }

    private fun cleared() {
        input = TextFieldValue()
        attached.clear()
        keep()
    }

    /** Writes the draft now rather than once typing pauses. */
    fun keep() = keeper.keep(draft)

    override fun onCleared() {
        keep()
        vm.outgoing.closed(session, delivered)
        vm.openDrafts -= keeping
        vm.closeConversation(session)
    }
}
