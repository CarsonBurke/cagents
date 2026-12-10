package dev.cagents.mobile.android.ui

import androidx.compose.animation.animateContentSize
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Block
import androidx.compose.material.icons.outlined.Check
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.onClick
import androidx.compose.ui.text.TextLayoutResult
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.SettledOutcome
import dev.cagents.mobile.client.SettledRequest

/** Whether [this] turned the request down. */
internal val SettledOutcome.refused: Boolean
    get() = this == SettledOutcome.Denied || this == SettledOutcome.Declined || this == SettledOutcome.PlanDeclined

/**
 * What the person answered to a request, where its card was: the outcome
 * and what was asked on one line, then what they chose and the note they
 * sent. What doesn't fit shows whole on a tap; a row that all fits isn't a
 * button, so TalkBack and the keyboard pass over it as text.
 */
@Composable
internal fun SettledRequestRow(settled: SettledRequest) {
    var open by rememberSaveable(settled.request, settled.at) { mutableStateOf(false) }
    // Which of its texts were cut short, collapsed: subject, answer, note.
    var cut by remember(settled) { mutableStateOf(setOf<Int>()) }
    fun measured(text: Int) = { layout: TextLayoutResult ->
        if (!open) cut = if (layout.hasVisualOverflow) cut + text else cut - text
    }
    val expandable = open || cut.isNotEmpty()
    val refused = settled.outcome.refused
    val spoken = buildString {
        append(settled.outcome.heading).append(": ").append(settled.subject)
        if (settled.answer.isNotEmpty()) append(". ").append(settled.answer)
        if (settled.note.isNotEmpty()) append(". Your note: ").append(settled.note)
    }
    Column(
        Modifier
            .fillMaxWidth()
            .then(
                if (expandable) {
                    Modifier.clickable(onClickLabel = if (open) "Show less" else "Show all") { open = !open }
                } else {
                    Modifier
                },
            )
            .clearAndSetSemantics {
                contentDescription = spoken
                if (expandable) {
                    onClick(if (open) "Show less" else "Show all") { open = !open; true }
                }
            }
            .padding(horizontal = 16.dp, vertical = 6.dp)
            .animateContentSize(),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Icon(
                if (refused) Icons.Outlined.Block else Icons.Outlined.Check,
                null,
                Modifier.size(16.dp),
                tint = if (refused) MaterialTheme.colorScheme.error else LocalStatusColors.current.success,
            )
            Spacer(Modifier.width(10.dp))
            Text(
                settled.outcome.heading,
                style = MaterialTheme.typography.bodyMedium,
                fontWeight = FontWeight.Medium,
            )
            Spacer(Modifier.width(8.dp))
            Text(
                settled.subject,
                style = MaterialTheme.typography.bodyMedium,
                fontFamily = if (settled.command) FontFamily.Monospace else null,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = if (open) Int.MAX_VALUE else 1,
                overflow = TextOverflow.Ellipsis,
                onTextLayout = measured(0),
                modifier = Modifier.weight(1f),
            )
        }
        val detail = Modifier.padding(start = 26.dp, top = 2.dp)
        if (settled.answer.isNotEmpty()) {
            Text(
                settled.answer,
                style = MaterialTheme.typography.bodySmall,
                maxLines = if (open) Int.MAX_VALUE else 2,
                overflow = TextOverflow.Ellipsis,
                onTextLayout = measured(1),
                modifier = detail,
            )
        }
        if (settled.note.isNotEmpty()) {
            Text(
                "Your note: ${settled.note}",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = if (open) Int.MAX_VALUE else 3,
                overflow = TextOverflow.Ellipsis,
                onTextLayout = measured(2),
                modifier = detail,
            )
        }
    }
}
