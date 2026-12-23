package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.android.push.AgentNotifications
import dev.cagents.mobile.client.NotifiedAnswer

/**
 * All that a notification [asked], and its answers, over whatever the person
 * is doing. The answers follow the request in the same scroll, so one too
 * long for the screen is read to its end before it can be answered.
 */
@Composable
internal fun ReviewRequest(asked: AgentNotifications.Asked, onAnswer: (NotifiedAnswer) -> Unit, onOpen: () -> Unit, onDismiss: () -> Unit) {
    AlertDialog(
        onDismissRequest = onDismiss,
        title = {
            Text(asked.agent, style = MaterialTheme.typography.titleLarge, maxLines = 2, overflow = TextOverflow.Ellipsis)
        },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState())) {
                listOfNotNull(asked.computer?.let { "On $it" }, asked.where).joinToString(" · ").ifEmpty { null }?.let {
                    Text(it, Modifier.padding(bottom = 8.dp), style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
                Text(asked.request, style = MaterialTheme.typography.bodyLarge, color = MaterialTheme.colorScheme.onSurface)
                QuickAnswers(
                    asked.answers.map { it.answer },
                    request = asked.answers.firstOrNull()?.token,
                    title = asked.agent,
                    live = true,
                    answering = null,
                ) { answer -> asked.answers.firstOrNull { it.answer == answer }?.let(onAnswer) }
            }
        },
        confirmButton = { TextButton(onClick = onOpen) { Text("Open conversation") } },
    )
}
