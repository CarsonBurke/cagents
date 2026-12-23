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
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import kotlinx.coroutines.delay
import kotlin.time.Duration.Companion.seconds

/**
 * Says, once the app is open again, that a message it was closed on wasn't
 * sent, or may not have been: which chat's, its words and what went with it.
 * Its draft stays in the chat unless the person discards it.
 */
@Composable
internal fun UnsentMessageDialog(computers: List<MainViewModel>, onOpen: (MainViewModel, String) -> Unit) {
    val lefts = computers.map { vm -> key(vm.id) { vm to vm.unconfirmed.left.collectAsStateWithLifecycle().value } }
    // The computer may be about to say that it arrived after all.
    var waited by remember { mutableStateOf(false) }
    LaunchedEffect(Unit) {
        delay(ANSWER_WAIT)
        waited = true
    }
    // One at a time, whichever computer's.
    val (vm, unsent) = lefts.firstNotNullOfOrNull { (vm, left) -> left.firstOrNull { it.untold && (waited || !it.askable) }?.let { vm to it } } ?: return
    val among by vm.among.collectAsStateWithLifecycle()
    val chat = "“${unsent.message.chat}”" + among?.let { " on $it" }.orEmpty()
    val message = unsent.message
    AlertDialog(
        onDismissRequest = { vm.unconfirmed.told(message.key) },
        title = { Text(if (unsent.maybeSent) "Message may have been sent" else "Message not sent") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text(
                    if (unsent.maybeSent) {
                        "${among ?: "Your computer"} didn’t confirm your message to “${message.chat}”. Check the chat before sending it again."
                    } else {
                        "The app was closed before your message to $chat went. It is still in the chat, ready to send again."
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
        dismissButton = { TextButton(onClick = { vm.discardUnsent(message.key) }) { Text("Discard") } },
    )
}

/** How long a message that may have arrived waits for the computer to say before the person is told. */
private val ANSWER_WAIT = 8.seconds
