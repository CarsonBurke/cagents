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
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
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
 * Its draft stays in the chat unless the person discards it. One at a time,
 * whichever of [computers] it was for.
 */
@Composable
internal fun UnsentMessageDialog(computers: List<MainViewModel>, onOpen: (MainViewModel, String) -> Unit) {
    val due = computers.mapNotNull { vm -> key(vm.id) { dueToTell(vm)?.let { vm to it } } }
    // Another computer's, due meanwhile, doesn't take the place of the one being read.
    var reading by remember { mutableStateOf<String?>(null) }
    val next = due.firstOrNull { (_, unsent) -> unsent.message.key == reading } ?: due.firstOrNull()
    SideEffect { reading = next?.second?.message?.key }
    next?.let { (vm, unsent) -> key(unsent.message.key) { Telling(vm, unsent, onOpen) } }
}

/** The next message of [vm]'s computer to tell the person of; null while the computer may be about to say that it arrived after all. */
@Composable
private fun dueToTell(vm: MainViewModel): Unconfirmed? {
    val left by vm.unconfirmed.left.collectAsStateWithLifecycle()
    val unsent = left.firstOrNull { it.untold }
    var waited by remember(unsent?.message?.key) { mutableStateOf(false) }
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    LaunchedEffect(unsent?.message?.key, lifecycle) {
        // Anew on coming back to the app, which has yet to connect.
        if (unsent != null) {
            lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
                waited = false
                delay(UnconfirmedMessages.ANSWER_WAIT)
                waited = true
            }
        }
    }
    return unsent?.takeIf { waited || !it.askable }
}

@Composable
private fun Telling(vm: MainViewModel, unsent: Unconfirmed, onOpen: (MainViewModel, String) -> Unit) {
    val among by vm.among.collectAsStateWithLifecycle()
    val message = unsent.message
    val chat = "“${message.chat}”" + among?.let { " on $it" }.orEmpty()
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
                        "${among ?: "Your computer"} didn’t confirm your message to “${message.chat}”. Check the chat before sending it again."
                    } else if (kept) {
                        "Your message to $chat wasn’t sent. It is still in the chat, ready to send again."
                    } else {
                        "Your message to $chat wasn’t sent, and is no longer in the chat."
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
                    onOpen(vm, message.session)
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
