package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.promptProblem
import dev.cagents.mobile.client.savedModelLabel
import dev.cagents.mobile.protocol.SavedConversation
import dev.cagents.mobile.protocol.SendMode

/** The [MessageBox] a saved chat goes on with: the model is the one it ran on, and sending resumes it. */
@Composable
internal fun ResumeBox(
    conversation: SavedConversation,
    message: ResumeMessage,
    dictating: Dictating,
    /** Whether it is being resumed. */
    busy: Boolean,
    live: Boolean,
    onSend: () -> Unit,
) {
    val focus = LocalFocusManager.current
    val problem = "This message is too long to send from the phone.".takeIf { promptProblem(message.text) != null }
    DictationNote(dictating)
    problem?.let { Note(it, error = true) }
    MessageBox(
        value = message.input,
        onValueChange = { message.input = it },
        placeholder = "Message",
        dictating = dictating,
        focus = remember { FocusRequester() },
        readOnly = !message.restored,
        enabled = !busy,
        problem = problem,
        modifier = Modifier.padding(horizontal = 8.dp).padding(top = 8.dp),
        add = {},
        model = {
            savedModelLabel(conversation.model)?.let { label ->
                ModelButton(conversation.provider, label, onChoose = null)
            }
        },
        send = {
            if (busy) {
                Box(
                    Modifier.size(48.dp).semantics {
                        contentDescription = "Resuming"
                        liveRegion = LiveRegionMode.Polite
                    },
                    Alignment.Center,
                ) { CircularProgressIndicator(Modifier.size(24.dp), strokeWidth = 2.dp) }
            } else {
                SendButton(SendMode.Send, enabled = live && message.text.isNotBlank() && problem == null, others = emptyList(), onStop = null) {
                    dictating.stop()
                    focus.clearFocus()
                    onSend()
                }
            }
        },
    )
}
