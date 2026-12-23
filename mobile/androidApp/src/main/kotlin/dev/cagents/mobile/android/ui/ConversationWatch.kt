package dev.cagents.mobile.android.ui

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftKeeper
import dev.cagents.mobile.protocol.SendMode
import kotlinx.coroutines.launch

/**
 * Follows one conversation from when its screen opens until it leaves the
 * back stack, and holds what the person is writing to it: its words and the
 * photos going with them. That draft is kept on the phone, so it is there
 * again after leaving the conversation or Android ending the app.
 */
internal class ConversationWatch(private val vm: MainViewModel, private val session: String) : ViewModel() {
    var input by mutableStateOf(TextFieldValue())
    val text: String get() = input.text
    private val draft: Draft get() = Draft(text, photos.images)

    var sending by mutableStateOf(false)
        private set

    /** Whether the draft kept before has been read back. Until then the field waits, so nothing typed is lost to it. */
    var restored by mutableStateOf(false)
        private set

    /** The photos going with the next message. */
    val photos = MessagePhotos(viewModelScope) { restored }

    /** For the computer it was opened on, even if the phone is set up for another meanwhile. */
    private val keeper = DraftKeeper(vm.drafts, vm.settings.value.computer, session, viewModelScope)

    init {
        vm.openConversation(session)
        // Sent from a screen of this conversation gone since: no longer a draft here either.
        viewModelScope.launch {
            keeper.deliveries.collect { sent -> if (draft == sent) cleared() }
        }
        viewModelScope.launch {
            val kept = keeper.restore()
            if (text.isEmpty()) input = TextFieldValue(kept.text, TextRange(kept.text.length))
            photos.restore(kept.images)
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

    /**
     * Sends the draft in [mode]; [done] says whether the computer took it.
     * The computer decides, as the desktop does, whether it runs a command.
     */
    fun send(mode: SendMode, done: (Boolean) -> Unit) {
        val draft = draft
        sending = true
        val sent = { delivered: Boolean ->
            sending = false
            if (delivered) {
                // Also once this screen has gone: the draft kept as it went is forgotten.
                keeper.delivered(draft)
                if (this.text == draft.text) input = TextFieldValue()
                // Photos added while it was sending stay for the next message.
                photos.sent(draft.images)
                // Now, so neither an earlier pause's write nor one due lingers as the draft.
                keep()
            }
            done(delivered)
        }
        vm.send(session, draft.text.trim(), mode, draft.images, sent)
    }

    private fun cleared() {
        input = TextFieldValue()
        photos.clear()
        keep()
    }

    /** Writes the draft now rather than once typing pauses. */
    fun keep() = keeper.keep(draft)

    override fun onCleared() {
        keep()
        vm.closeConversation(session)
    }
}
