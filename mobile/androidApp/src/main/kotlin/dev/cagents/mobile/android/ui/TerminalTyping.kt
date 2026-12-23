package dev.cagents.mobile.android.ui

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftKeeper
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.TerminalKey
import dev.cagents.mobile.protocol.TerminalScreen
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlin.time.Duration.Companion.seconds

/**
 * What the person types into one terminal agent: its draft, kept as a
 * conversation's is, the Ctrl key held for the next one, and what the
 * computer last refused. What is typed names the `screen` it was typed on, by
 * [TerminalScreen.number].
 */
internal class TerminalTyping(private val vm: MainViewModel, private val session: String) : ViewModel() {
    var input by mutableStateOf(TextFieldValue())
        private set

    /** Whether the draft kept before has been read back. Until then the field waits, so nothing typed is lost to it. */
    var restored by mutableStateOf(false)
        private set

    /** Whether Ctrl is held with the next key pressed or typed. */
    var ctrl by mutableStateOf(false)

    /** Whether the draft is on its way to the terminal. */
    var sending by mutableStateOf(false)
        private set

    /** The question just answered, whose choices wait for the screen to move on. */
    var answered by mutableStateOf<String?>(null)
        private set

    /** Why the computer didn't take the last thing typed, until the next. */
    var refusal by mutableStateOf<String?>(null)
        private set

    private val keeper = DraftKeeper(vm.drafts, vm.settings.value.computer, session, viewModelScope)

    init {
        // Sent from a screen of this terminal gone since: no longer a draft here either.
        viewModelScope.launch {
            keeper.deliveries.collect { sent -> if (Draft(input.text) == sent) clear() }
        }
        viewModelScope.launch {
            val kept = keeper.restore()
            if (input.text.isEmpty()) input = TextFieldValue(kept.text, TextRange(kept.text.length))
            restored = true
            snapshotFlow { Draft(input.text) }.collect(keeper::edited)
        }
    }

    /** The field changed to [value]. With Ctrl held, a character typed goes to the terminal as its key instead. */
    fun edit(screen: Long, value: TextFieldValue) {
        val typed = if (ctrl) insertedCharacter(input.text, value.text, value.selection.end) else null
        if (typed == null) {
            input = value
            return
        }
        // The field as it was, letting go of what the keyboard was composing.
        input = TextFieldValue(input.text, input.selection)
        press(screen, if (typed == '\n') TerminalKey.Named.Enter else TerminalKey.Character(typed.lowercaseChar()))
    }

    fun press(screen: Long, key: TerminalKey, ctrl: Boolean = false, shift: Boolean = false) {
        val held = ctrl || this.ctrl
        this.ctrl = false
        type(Call.PressTerminalKey(session, screen, key, ctrl = held, shift = shift)) {}
    }

    /** Pastes the draft and presses Enter; refused, it stays to be changed or sent again. */
    fun send(screen: Long) {
        val draft = Draft(input.text)
        sending = true
        type(Call.PasteTerminal(session, screen, draft.text, submit = true)) { taken ->
            sending = false
            if (taken) {
                // Also once this screen has gone: the draft kept as it went is forgotten.
                keeper.delivered(draft)
                if (input.text == draft.text) clear()
            }
        }
    }

    /**
     * Answers the question [prompt] with its choice [number]. Its choices
     * wait meanwhile, so a second tap isn't a second answer; if the terminal
     * still asks a while later, they can be tapped again.
     */
    fun choose(prompt: String, number: Int) {
        answered = prompt
        type(Call.ChooseInTerminal(session, prompt, number)) { taken ->
            if (!taken) answered = null
        }
        viewModelScope.launch {
            delay(ANSWER_SHOWS)
            if (answered == prompt) answered = null
        }
    }

    private fun type(call: Call.TypeInTerminal, done: (Boolean) -> Unit) {
        refusal = null
        vm.typeInTerminal(call) { failure ->
            if (failure != null) refusal = failure
            done(failure == null)
        }
    }

    private fun clear() {
        input = TextFieldValue()
        keep()
    }

    /** Writes the draft now rather than once typing pauses. */
    fun keep() = keeper.keep(Draft(input.text))

    override fun onCleared() = keep()
}

/** The one character [after] has more than [before], typed just before [cursor]; null for any other change. */
internal fun insertedCharacter(before: String, after: String, cursor: Int): Char? {
    if (after.length != before.length + 1 || cursor !in 1..after.length) return null
    return after[cursor - 1].takeIf { after.removeRange(cursor - 1, cursor) == before }
}

/** How long an answered question's choices wait for the screen to show what came of it. */
private val ANSWER_SHOWS = 5.seconds
