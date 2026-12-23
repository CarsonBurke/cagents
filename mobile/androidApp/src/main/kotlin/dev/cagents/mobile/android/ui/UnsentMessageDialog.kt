package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.delay

/**
 * Says, once the app is open again, that a message it was closed on wasn't
 * sent, or may not have been: which chat's, its words and what went with it.
 * Its draft stays in the chat unless the person discards it.
 */
@Composable
internal fun UnsentMessageDialog(vm: MainViewModel, onOpen: (String) -> Unit) {
    val left by vm.unconfirmed.left.collectAsStateWithLifecycle()
    val unsent = left.firstOrNull { it.untold } ?: return
    // The computer may be about to say that it arrived after all.
    var waited by remember(unsent.message.key) { mutableStateOf(false) }
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    LaunchedEffect(unsent.message.key, lifecycle) {
        // Anew on coming back to the app, which has yet to connect.
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            waited = false
            delay(UnconfirmedMessages.ANSWER_WAIT)
            waited = true
        }
    }
    if (unsent.askable && !waited) return
    val message = unsent.message
    // Not if it was changed since, or let go with its computer's drafts.
    val inChat by produceState<Boolean?>(null, message) { value = vm.unconfirmed.inChat(message) }
    val kept = inChat ?: return
    AlertDialog(
        onDismissRequest = { vm.unconfirmed.told(message.key) },
        title = { Text(if (unsent.maybeSent) "Message may have been sent" else "Message not sent") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text(
                    if (unsent.maybeSent) {
                        "Your computer didn’t confirm your message to “${message.chat}”. Check the chat before sending it again."
                    } else if (kept) {
                        "Your message to “${message.chat}” wasn’t sent. It is still in the chat, ready to send again."
                    } else {
                        "Your message to “${message.chat}” wasn’t sent, and is no longer in the chat."
                    },
                )
                if (message.text.isNotBlank()) {
                    SelectionContainer {
                        Text(
                            message.text.trim(),
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurface,
                            maxLines = 6,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
                attachmentsOf(message)?.let { Text("With $it", style = MaterialTheme.typography.bodySmall) }
            }
        },
        confirmButton = {
            TextButton(
                onClick = {
                    vm.unconfirmed.told(message.key)
                    onOpen(message.session)
                },
            ) { Text("Open chat") }
        },
        dismissButton = {
            if (kept) {
                TextButton(onClick = { vm.discardUnsent(message.key) }) { Text(if (unsent.maybeSent) "Delete draft" else "Discard") }
            } else {
                TextButton(onClick = { vm.unconfirmed.dismiss(message.key) }) { Text("OK") }
            }
        },
    )
}
